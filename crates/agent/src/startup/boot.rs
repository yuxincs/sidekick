//! Headless boot registration belongs to the CLI, never the daemon's IPC API.
use super::{NativeStartup, StartupControl, StartupMode, executable, startup_path};
use crate::daemon::Profile;
use anyhow::{Context, Result, ensure};
use std::path::Path;

#[cfg(unix)]
mod unix;
#[cfg(any(windows, test))]
mod windows;

#[cfg(unix)]
use unix::NativeBoot;
#[cfg(windows)]
use windows::NativeBoot;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Registration {
    #[default]
    Absent,
    // System managers can disable a job without removing its definition.
    Installed {
        enabled: bool,
    },
}

impl Registration {
    fn enabled(self) -> bool {
        self == Self::Installed { enabled: true }
    }
}

trait BootControl {
    fn state(&self) -> Result<Registration>;
    fn set_enabled(&self, enabled: bool) -> Result<()>;
}

#[cfg(unix)]
pub fn check_account() -> Result<()> {
    let uid = rustix::process::getuid();
    ensure!(
        !uid.is_root() && uid == rustix::process::geteuid(),
        "Run Sidekick as your regular account, without sudo. Sidekick will request approval for system registration only."
    );
    Ok(())
}

fn registration(dir: &Path) -> Result<NativeBoot> {
    NativeBoot::new(&executable()?, startup_path(dir)?)
}

pub fn ensure_login_allowed(dir: &Path) -> Result<()> {
    ensure!(
        !registration(dir)?.state()?.enabled(),
        "Sidekick already starts at boot. Use sidekick startup tray to switch to login."
    );
    Ok(())
}

pub fn configure(profile: &Profile, mode: Option<StartupMode>) -> Result<StartupMode> {
    let login = NativeStartup::new(profile.config_override.as_deref())?;
    let boot = registration(&profile.dir)?;
    change(&login, &boot, mode)
}

fn change(
    login: &impl StartupControl,
    boot: &impl BootControl,
    request: Option<StartupMode>,
) -> Result<StartupMode> {
    use StartupMode::{Boot, Off};
    let at_login = login.mode()?;
    let at_boot = boot.state()?;
    let Some(mode) = request else {
        return Ok(if at_boot.enabled() { Boot } else { at_login });
    };

    // Preserve the existing mode if the OS rejects the new registration.
    if mode == Boot {
        if !at_boot.enabled() {
            boot.set_enabled(true)?;
        }
        if at_login != Off
            && let Err(err) = login.set_mode(Off)
        {
            if !at_boot.enabled() {
                boot.set_enabled(false)
                    .context("Could not roll back boot registration")?;
            }
            return Err(err);
        }
    } else {
        if mode != at_login {
            login.set_mode(mode)?;
        }
        if at_boot != Registration::Absent
            && let Err(err) = boot.set_enabled(false)
        {
            if mode != at_login {
                login
                    .set_mode(at_login)
                    .context("Could not restore the login setting")?;
            }
            return Err(err);
        }
    }
    let expected = if mode == Boot {
        Registration::Installed { enabled: true }
    } else {
        Registration::Absent
    };
    ensure!(
        boot.state()? == expected,
        "Could not verify the boot setting"
    );
    let expected_login = if mode == Boot { Off } else { mode };
    ensure!(
        login.mode()? == expected_login,
        "Could not verify the login setting"
    );
    Ok(mode)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    struct Login(Cell<StartupMode>, bool);
    impl StartupControl for Login {
        fn mode(&self) -> Result<StartupMode> {
            Ok(self.0.get())
        }
        fn set_mode(&self, mode: StartupMode) -> Result<()> {
            ensure!(!self.1, "Login settings are read-only");
            assert_ne!(mode, StartupMode::Boot);
            self.0.set(mode);
            Ok(())
        }
    }

    #[derive(Default)]
    struct Boot {
        state: Cell<Registration>,
        deny: Cell<bool>,
    }
    impl BootControl for Boot {
        fn state(&self) -> Result<Registration> {
            Ok(self.state.get())
        }
        fn set_enabled(&self, enabled: bool) -> Result<()> {
            let state = if enabled {
                Registration::Installed { enabled }
            } else {
                Registration::Absent
            };
            assert_ne!(self.state.get(), state);
            ensure!(!self.deny.get(), "Permission denied");
            self.state.set(state);
            Ok(())
        }
    }

    #[test]
    fn boot_and_login_are_mutually_exclusive_and_idempotent() {
        let login = Login(Cell::new(StartupMode::Headless), false);
        let boot = Boot::default();
        for mode in [
            StartupMode::Boot,
            StartupMode::Boot,
            StartupMode::Tray,
            StartupMode::Boot,
            StartupMode::Off,
            StartupMode::Off,
        ] {
            assert_eq!(change(&login, &boot, Some(mode)).unwrap(), mode);
            assert_eq!(change(&login, &boot, None).unwrap(), mode);
            assert_eq!(boot.state.get().enabled(), mode == StartupMode::Boot);
            assert!(!boot.state.get().enabled() || !login.is_enabled().unwrap());
        }
    }

    #[test]
    fn denied_approval_keeps_the_previous_startup_mode() {
        let login = Login(Cell::new(StartupMode::Tray), false);
        let boot = Boot::default();
        boot.deny.set(true);
        assert!(change(&login, &boot, Some(StartupMode::Boot)).is_err());
        assert_eq!(change(&login, &boot, None).unwrap(), StartupMode::Tray);
        login.0.set(StartupMode::Off);
        boot.state.set(Registration::Installed { enabled: true });
        assert!(change(&login, &boot, Some(StartupMode::Headless)).is_err());
        assert!(!login.is_enabled().unwrap());
        assert_eq!(change(&login, &boot, None).unwrap(), StartupMode::Boot);
    }

    #[test]
    fn failed_login_removal_rolls_back_the_new_boot_job() {
        let login = Login(Cell::new(StartupMode::Tray), true);
        let boot = Boot::default();
        assert!(change(&login, &boot, Some(StartupMode::Boot)).is_err());
        assert_eq!(boot.state.get(), Registration::Absent);
        assert_eq!(change(&login, &boot, None).unwrap(), StartupMode::Tray);
    }

    #[test]
    fn disabled_jobs_can_be_removed_or_reenabled() {
        let login = Login(Cell::new(StartupMode::Off), false);
        let boot = Boot::default();
        for mode in [StartupMode::Off, StartupMode::Boot] {
            boot.state.set(Registration::Installed { enabled: false });
            assert_eq!(change(&login, &boot, None).unwrap(), StartupMode::Off);
            assert_eq!(change(&login, &boot, Some(mode)).unwrap(), mode);
            assert_eq!(
                boot.state.get() == Registration::Absent,
                mode == StartupMode::Off
            );
        }
    }
}
