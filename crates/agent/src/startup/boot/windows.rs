//! Per-account Windows Task Scheduler boot registration. Only schtasks prompts
//! for the account password, and only on an explicit, interactive installation.
use super::super::{windows_arguments, xml_text};
#[cfg(windows)]
use super::Registration;
use anyhow::{Result, ensure};
use std::{path::Path, process::Command};

pub(super) struct NativeBoot {
    sid: String,
    executable: String,
    arguments: String,
}

impl NativeBoot {
    #[cfg(windows)]
    pub(super) fn new(executable: &str, profile: &str) -> Result<Self> {
        Self::for_user(crate::control::current_user_sid()?, executable, profile)
    }

    fn for_user(sid: String, executable: &str, profile: &str) -> Result<Self> {
        for path in [executable, profile] {
            ensure!(
                !path.contains('"') && !path.chars().any(char::is_control),
                "Windows boot paths cannot contain quotes or control characters"
            );
        }
        Ok(Self {
            sid,
            executable: executable.into(),
            // Task Scheduler stores the executable separately from its arguments.
            arguments: windows_arguments(executable, Some(profile), true)[1..].join(" "),
        })
    }

    fn matches_target(
        &self,
        user: &str,
        executable: &str,
        arguments: &str,
        account_name: impl FnOnce() -> Result<String>,
    ) -> Result<bool> {
        // Windows can normalize the principal SID to DOMAIN\user. Only look
        // up our own name, never a potentially unrelated account from a task.
        Ok(self.executable == executable
            && self.arguments == arguments
            && (user == self.sid
                || (user.contains('\\') && user.eq_ignore_ascii_case(&account_name()?))))
    }

    fn name(&self) -> String {
        format!("Sidekick.Boot.{}", self.sid)
    }

    fn create_command(&self, tool: &Path, xml: &Path) -> Command {
        // /RP * prompts in schtasks. Never force overwrite if another task
        // appeared since our lookup. Keep stdout clear for CLI JSON.
        let mut cmd = Command::new(tool);
        cmd.args(["/Create", "/TN", &self.name(), "/XML"])
            .arg(xml)
            .args(["/RP", "*"])
            .stdout(std::io::stderr());
        cmd
    }

    fn xml(&self) -> Result<String> {
        // Check only on installation. Task Scheduler expands variables and
        // event placeholders even without a shell, unlike login startup.
        for value in [&self.executable, &self.arguments] {
            ensure!(
                !value.contains('%') && !value.contains("$("),
                "Windows boot paths cannot contain % or $("
            );
        }
        Ok(format!(
            r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <Triggers><BootTrigger><Enabled>true</Enabled></BootTrigger></Triggers>
  <Principals><Principal id="Sidekick">
    <UserId>{}</UserId><LogonType>Password</LogonType><RunLevel>LeastPrivilege</RunLevel>
  </Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
  </Settings>
  <Actions Context="Sidekick"><Exec>
    <Command>{}</Command><Arguments>{}</Arguments>
  </Exec></Actions>
</Task>"#,
            self.sid,
            xml_text(&self.executable),
            xml_text(&self.arguments)
        ))
    }
}

#[cfg(windows)]
impl super::BootControl for NativeBoot {
    fn state(&self) -> Result<Registration> {
        self.registration(None)
    }

    fn set_enabled(&self, enabled: bool) -> Result<()> {
        use anyhow::Context;
        self.registration(Some(enabled)).context(
            "Manage boot startup in an administrator terminal for the paired Windows account",
        )?;
        Ok(())
    }
}

#[cfg(windows)]
#[expect(
    unsafe_code,
    reason = "Use local Task Scheduler and locate the system schtasks.exe"
)]
mod native {
    use super::{NativeBoot, Registration};
    use anyhow::{Context, Result, ensure};
    use std::{
        ffi::OsString,
        io::{self, IsTerminal, Write},
        os::windows::ffi::OsStringExt,
        path::PathBuf,
    };
    use windows::{
        Win32::{
            Foundation::{
                ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, RPC_E_CHANGED_MODE, VARIANT_BOOL,
            },
            System::{
                Com::{
                    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
                    CoUninitialize,
                },
                SystemInformation::GetSystemDirectoryW,
                TaskScheduler::{
                    IExecAction, ITaskDefinition, ITaskService, TASK_ACTION_EXEC, TASK_ACTION_TYPE,
                    TASK_LOGON_PASSWORD, TASK_LOGON_TYPE, TASK_RUNLEVEL_LUA, TASK_RUNLEVEL_TYPE,
                    TASK_TRIGGER_BOOT, TASK_TRIGGER_TYPE2, TaskScheduler,
                },
                Variant::VARIANT,
            },
        },
        core::{BSTR, Interface},
    };
    use windows_sys::Win32::Security::Authentication::Identity::{
        GetUserNameExW, NameSamCompatible,
    };

    fn current_account_name() -> Result<String> {
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        // SAFETY: The buffer has room for len UTF-16 units. On success Windows
        // returns the number written excluding the terminating NUL.
        if unsafe { GetUserNameExW(NameSamCompatible, buf.as_mut_ptr(), &mut len) } == 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(String::from_utf16(&buf[..len as usize])?)
    }

    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            // SAFETY: Only created for successful CoInitializeEx on this thread.
            unsafe { CoUninitialize() }
        }
    }

    struct Scheduler {
        // Drop the COM interface before leaving this thread's apartment.
        service: ITaskService,
        _apartment: Option<Apartment>,
    }

    impl Scheduler {
        fn connect() -> Result<Self> {
            // SAFETY: Use this thread's existing apartment if its model differs.
            // Otherwise balance both S_OK and S_FALSE after dropping COM objects.
            let init = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            let apartment = if init == RPC_E_CHANGED_MODE {
                None
            } else {
                init.ok()?;
                Some(Apartment)
            };
            let empty = VARIANT::default();
            // SAFETY: Connect to the local service with the current account.
            // All values stay in this apartment and outlive their COM calls.
            let service: ITaskService =
                unsafe { CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)? };
            // SAFETY: Empty variants select the local scheduler and current identity.
            unsafe { service.Connect(&empty, &empty, &empty, &empty)? };
            Ok(Self {
                service,
                _apartment: apartment,
            })
        }
    }

    impl NativeBoot {
        fn create(&self) -> Result<()> {
            ensure!(
                io::stdin().is_terminal() && io::stderr().is_terminal(),
                "Windows needs an interactive terminal to prompt for the account password"
            );
            let mut dir = [0u16; 512];
            // SAFETY: The API receives the full writable buffer and its length.
            let n = unsafe { GetSystemDirectoryW(Some(&mut dir)) } as usize;
            ensure!(
                n > 0 && n < dir.len(),
                "Cannot locate the Windows system directory"
            );
            let tool = PathBuf::from(OsString::from_wide(&dir[..n])).join("schtasks.exe");
            let mut file = tempfile::Builder::new().suffix(".xml").tempfile()?;
            file.write_all(
                &format!("\u{feff}{}", self.xml()?)
                    .encode_utf16()
                    .flat_map(u16::to_le_bytes)
                    .collect::<Vec<_>>(),
            )?;
            let path = file.into_temp_path();
            let status = self.create_command(&tool, &path).status()?;
            ensure!(
                status.success(),
                "Windows did not register the Sidekick boot task"
            );
            Ok(())
        }

        pub(super) fn registration(&self, requested: Option<bool>) -> Result<Registration> {
            let scheduler = Scheduler::connect()?;
            let name = BSTR::from(self.name());
            // SAFETY: The root path BSTR is valid for the call on this thread.
            let folder = unsafe { scheduler.service.GetFolder(&BSTR::from(r"\"))? };
            // SAFETY: folder and name remain valid for the synchronous query.
            let task = match unsafe { folder.GetTask(&name) } {
                Ok(task) => task,
                Err(e)
                    if e.code() == ERROR_FILE_NOT_FOUND.to_hresult()
                        || e.code() == ERROR_PATH_NOT_FOUND.to_hresult() =>
                {
                    if requested != Some(true) {
                        return Ok(Registration::Absent);
                    }
                    self.create()?;
                    // SAFETY: Query the same folder after schtasks has returned.
                    unsafe { folder.GetTask(&name) }
                        .context("Could not verify Windows boot task")?
                }
                Err(e) => return Err(e.into()),
            };
            // SAFETY: The task and its definition belong to this apartment.
            let definition = unsafe { task.Definition()? };
            if !self.matches(&definition)? {
                ensure!(
                    requested.is_none(),
                    "Another profile or program owns the Windows boot task"
                );
                return Ok(Registration::Absent);
            }
            // SAFETY: The local task and all parameters are valid for these
            // calls. Only change the task after verifying its account and action.
            unsafe {
                match requested {
                    Some(false) => {
                        folder.DeleteTask(&name, 0)?;
                        return Ok(Registration::Absent);
                    }
                    Some(true) if !task.Enabled()?.as_bool() => task.SetEnabled(true.into())?,
                    _ => {}
                }
                Ok(Registration::Installed {
                    enabled: task.Enabled()?.as_bool(),
                })
            }
        }

        fn matches(&self, def: &ITaskDefinition) -> Result<bool> {
            let (mut user, mut path, mut args) = (BSTR::new(), BSTR::new(), BSTR::new());
            let (mut logon, mut level) =
                (TASK_LOGON_TYPE::default(), TASK_RUNLEVEL_TYPE::default());
            let (mut actions, mut triggers) = (0, 0);
            let (mut trigger_type, mut enabled) =
                (TASK_TRIGGER_TYPE2::default(), VARIANT_BOOL::default());
            // SAFETY: Inspect the current apartment's task with initialized,
            // correctly typed output storage. Scheduler collections are 1-based.
            unsafe {
                let principal = def.Principal()?;
                principal.UserId(&mut user)?;
                principal.LogonType(&mut logon)?;
                principal.RunLevel(&mut level)?;
                let list = def.Actions()?;
                let starts = def.Triggers()?;
                list.Count(&mut actions)?;
                starts.Count(&mut triggers)?;
                if actions != 1
                    || triggers != 1
                    || logon != TASK_LOGON_PASSWORD
                    || level != TASK_RUNLEVEL_LUA
                {
                    return Ok(false);
                }
                let trigger = starts.get_Item(1)?;
                trigger.Type(&mut trigger_type)?;
                trigger.Enabled(&mut enabled)?;
                if trigger_type != TASK_TRIGGER_BOOT || !enabled.as_bool() {
                    return Ok(false);
                }
                let action = list.get_Item(1)?;
                let mut kind = TASK_ACTION_TYPE::default();
                action.Type(&mut kind)?;
                if kind != TASK_ACTION_EXEC {
                    return Ok(false);
                }
                let action: IExecAction = action.cast()?;
                action.Path(&mut path)?;
                action.Arguments(&mut args)?;
            }
            self.matches_target(
                &String::try_from(user)?,
                &String::try_from(path)?,
                &String::try_from(args)?,
                current_account_name,
            )
        }
    }

    #[test]
    fn scheduler_parses_the_task_in_memory_without_registering_it() -> Result<()> {
        let task = NativeBoot::new(r"C:\A & B\sidekick.exe", r"C:\Users\李 & Jane")?;
        let xml = BSTR::from(task.xml()?);
        let scheduler = Scheduler::connect()?;
        // SAFETY: Zero is the reserved flags value. The definition is local to
        // this apartment and the XML stays alive throughout parsing.
        let definition = unsafe {
            let definition = scheduler.service.NewTask(0)?;
            definition.SetXmlText(&xml)?;
            definition
        };
        assert!(task.matches(&definition)?);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SID: &str = "S-1-5-21-1000";
    const PROGRAM: &str = r"C:\Program Files\A & B\sidekick.exe";

    #[test]
    fn boot_task_is_private_to_the_user_and_profile() {
        let task = NativeBoot::for_user(SID.into(), PROGRAM, r"C:\Users\李 & Jane").unwrap();
        let xml = task.xml().unwrap();
        assert!(xml.contains("<BootTrigger>"));
        assert!(xml.contains("<UserId>S-1-5-21-1000</UserId><LogonType>Password</LogonType>"));
        assert!(xml.contains("<RunLevel>LeastPrivilege</RunLevel>"));
        assert!(xml.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(xml.contains(r"<Command>C:\Program Files\A &amp; B\sidekick.exe</Command>"));
        assert!(xml.contains(
            r"<Arguments>--autostart --headless --config-dir &quot;C:\Users\李 &amp; Jane&quot;</Arguments>"
        ));
        let other = NativeBoot::for_user(SID.into(), PROGRAM, r"D:\").unwrap();
        assert_eq!(other.name(), task.name());
        assert!(
            !task
                .matches_target(SID, PROGRAM, &other.arguments, || unreachable!())
                .unwrap()
        );
        assert!(other.arguments.ends_with(r#""D:\\""#));
        let other = NativeBoot::for_user("S-1-5-21-1001".into(), PROGRAM, r"D:\").unwrap();
        assert_ne!(other.name(), task.name());
    }

    #[test]
    fn task_must_match_the_exact_program_and_current_account() {
        let task = NativeBoot::for_user(SID.into(), PROGRAM, r"C:\profile").unwrap();
        let matches = |user: &str, path: &str| {
            task.matches_target(user, path, &task.arguments, || Ok(r"DESKTOP\Jane".into()))
                .unwrap()
        };
        assert!(matches(SID, PROGRAM));
        assert!(matches(r"desktop\Jane", PROGRAM));
        assert!(!matches(r"OTHER\Jane", PROGRAM));
        assert!(!matches("S-1-5-21-1001", PROGRAM));
        assert!(!matches(SID, r"D:\sidekick.exe"));
    }

    #[test]
    fn only_windows_prompts_for_the_password_and_registration_never_forces_replacement() {
        let task = NativeBoot::for_user(SID.into(), PROGRAM, r"C:\profile").unwrap();
        let tool = Path::new(r"C:\Windows\System32\schtasks.exe");
        let cmd = task.create_command(tool, Path::new(r"C:\Temp files\task.xml"));
        assert_eq!(cmd.get_program(), tool);
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            [
                "/Create",
                "/TN",
                &task.name(),
                "/XML",
                r"C:\Temp files\task.xml",
                "/RP",
                "*"
            ]
        );
    }

    #[test]
    fn boot_paths_cannot_expand_or_add_arguments() {
        for path in [
            r"C:\%TEMP%",
            r"C:\$(Event)",
            "C:\\dir\" --tray",
            "C:\\dir\n",
        ] {
            assert!(
                NativeBoot::for_user(SID.into(), PROGRAM, path)
                    .and_then(|t| t.xml())
                    .is_err()
            );
            assert!(
                NativeBoot::for_user(SID.into(), path, PROGRAM)
                    .and_then(|t| t.xml())
                    .is_err()
            );
        }
    }
}
