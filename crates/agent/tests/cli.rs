//! Exercise the packaged entry point. Every command uses a disposable profile.
use serde_json::{Value, json};
use std::{
    fs, io,
    path::Path,
    process::{Child, Command, Output, Stdio},
    sync::Barrier,
    thread,
    time::{Duration, Instant},
};
use tokio::io::AsyncWriteExt;

fn cli(dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_sidekick"));
    command.arg("--config-dir").arg(dir).stdin(Stdio::null());
    #[cfg(unix)]
    command
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir.join(".config"));
    command
}

fn success(output: Output) -> String {
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn invoke(dir: &Path, args: &[&str]) -> io::Result<Output> {
    invoke_with_input(dir, args, None)
}

// Bound both the launcher lifetime and pipe closure. A detached agent that
// inherits its launcher's output pipes would otherwise hang a CLI client.
fn invoke_with_input(dir: &Path, args: &[&str], input: Option<&[u8]>) -> io::Result<Output> {
    let mut command = tokio::process::Command::from(cli(dir));
    command.args(args).kill_on_drop(true);
    let output = async {
        let Some(input) = input else {
            return command.output().await;
        };
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        child.stdin.take().unwrap().write_all(input).await?;
        child.wait_with_output().await
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result =
        runtime.block_on(async { tokio::time::timeout(Duration::from_secs(15), output).await });
    // Windows uses blocking reads for process pipes. Dropping the runtime on
    // timeout would wait for EOF forever, before StopOnDrop can stop the daemon.
    runtime.shutdown_timeout(Duration::from_secs(1));
    result?
}

fn run(dir: &Path, args: &[&str]) -> Value {
    let output = invoke(dir, &[args, &["--json"]].concat())
        .unwrap_or_else(|error| panic!("sidekick {args:?} failed: {error}"));
    serde_json::from_str(&success(output)).unwrap()
}

fn headless_pid(status: &Value) -> u64 {
    assert_eq!(status["running"], true, "{status}");
    assert_eq!(status["headless"], true, "{status}");
    let pid = status["pid"].as_u64().expect("missing process ID");
    assert!(pid > 0);
    pid
}

fn assert_stopped(status: &Value) {
    assert_eq!(status["running"], false, "{status}");
    assert_eq!(status["headless"], false, "{status}");
    assert_eq!(status.get("pid"), Some(&Value::Null));
    assert_eq!(status["connection"], "stopped");
}

fn assert_profile(status: &Value, expected: &Value) {
    for key in ["device", "exposure", "sample_interval_seconds"] {
        assert_eq!(status[key], expected[key], "{key}");
    }
}

#[test]
fn help_errors_and_invalid_inputs_leave_the_profile_untouched() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("new profile");
    let _cleanup = StopOnDrop(&dir);
    let help = success(invoke(&dir, &["--help"]).unwrap());
    assert!(help.contains("--start-on-boot"));
    let startup_help = success(invoke(&dir, &["startup", "--help"]).unwrap());
    assert!(startup_help.contains("boot") && startup_help.contains("before login"));
    for args in [
        &["--version"][..],
        &["config", "set", "--help"],
        &["pair", "--help"],
    ] {
        assert!(!success(invoke(&dir, args).unwrap()).is_empty());
    }
    for args in [
        &["config", "set"][..],
        &["config", "set", "--json"],
        &["config", "set", "--shutdown", "maybe"],
        &["config", "set", "--cpu", "on", "--interval", "0"],
        &["config", "set", "--interval", "3601"],
        &["config", "set", "--cpu", "off", "--cpu", "on"],
        &["pair", "http://localhost", "--code-stdin"],
        &["pair", "https://ha.local/?token=sensitive", "--code-stdin"],
        &["startup", "invalid"],
        &["--start-on-boot", "status"],
        &["--start-on-boot", "--tray"],
        &["--start-on-boot", "--foreground"],
        &["--headless", "status"],
        &["--foreground", "status"],
        &["--foreground", "--json"],
        &["--json"],
    ] {
        let output = invoke(&dir, args).unwrap();
        assert!(!output.status.success(), "{args:?}");
        assert!(!output.stderr.is_empty());
        assert!(!String::from_utf8_lossy(&output.stderr).contains("sensitive"));
    }
    let output = invoke_with_input(
        &dir,
        &["pair", "https://ha.local", "--code-stdin"],
        Some(b"my-secret-input\n"),
    )
    .unwrap();
    assert!(!output.status.success());
    assert!(!format!("{output:?}").contains("my-secret-input"));
    assert!(!dir.exists());
}

#[test]
fn offline_updates_preserve_identity_and_do_not_disclose_enrollment() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let initial = run(dir, &["config", "show"]);
    assert_stopped(&initial);
    assert_eq!(initial["paired"], false);
    assert_eq!(initial["sample_interval_seconds"], 5);
    assert_eq!(initial["metrics"], json!({}));
    assert!(
        initial["exposure"]
            .as_object()
            .unwrap()
            .values()
            .all(|v| v == false)
    );

    let path = dir.join("config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    config["enrollment"] = json!({
        "url":"https://ha.local", "credential_id":"private-id", "instance_id":"private-instance"
    });
    fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    let status = run(
        dir,
        &[
            "config",
            "set",
            "--cpu",
            "on",
            "--memory",
            "on",
            "--cpu-temperature",
            "on",
            "--gpu-temperature",
            "on",
            "--audio",
            "on",
            "--shutdown",
            "on",
            "--interval",
            "3600",
        ],
    );
    assert_eq!(status["device"], initial["device"]);
    assert_eq!(status["paired"], true);
    #[cfg(target_os = "macos")]
    assert_eq!(status["credential_store"], "keychain");
    #[cfg(target_os = "linux")]
    assert_eq!(status["credential_store"], "file");
    #[cfg(windows)]
    assert_eq!(status["credential_store"], "credential-manager");
    assert_eq!(status["url"], "https://ha.local");
    assert!(
        status["exposure"]
            .as_object()
            .unwrap()
            .values()
            .all(|v| v == true)
    );
    assert!(!status.to_string().contains("private-"));
    let changed = run(
        dir,
        &["config", "set", "--audio", "off", "--shutdown", "off"],
    );
    assert_eq!(changed["sample_interval_seconds"], 3600);
    assert_eq!(
        changed["exposure"],
        json!({
            "cpu":true, "memory":true, "cpu_temperature":true, "gpu_temperature":true,
            "shutdown":false, "audio":false
        })
    );
    assert_eq!(run(dir, &["status"]), changed);
    let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["enrollment"], config["enrollment"]);
    let text = success(invoke(dir, &["status"]).unwrap());
    assert!(text.contains("3600 s") && !text.contains("private-"));
}

#[cfg(unix)]
#[test]
fn login_modes_are_saved_only_in_the_temporary_home() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("profile with spaces & unicode-ü");
    #[cfg(target_os = "macos")]
    let path = dir.join("Library/LaunchAgents/dev.HostAgent.HostAgent.plist");
    #[cfg(target_os = "linux")]
    let path = dir.join(".config/autostart/dev.HostAgent.HostAgent.desktop");
    for mode in ["tray", "headless", "off"] {
        assert_eq!(run(&dir, &["startup", mode])["startup"], mode);
        assert_eq!(run(&dir, &["startup"])["startup"], mode);
        if mode == "off" {
            assert!(!path.exists());
        } else {
            let entry = fs::read_to_string(&path).unwrap();
            assert!(entry.contains("--config-dir") && entry.contains("unicode-ü"));
            assert_eq!(entry.contains("--headless"), mode == "headless");
        }
    }
}

#[test]
fn old_or_busy_agents_never_receive_a_second_writer() {
    use fs2::FileExt;
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let original = run(dir, &["status"]);
    let lock = fs::File::options()
        .read(true)
        .write(true)
        .open(dir.join("agent.lock"))
        .unwrap();
    lock.try_lock_exclusive().unwrap();
    let output = invoke(dir, &["config", "set", "--shutdown", "on"]).unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("restart"));
    drop(lock);
    assert_eq!(run(dir, &["status"]), original);
}

struct Foreground(Child);

#[cfg(unix)]
impl Foreground {
    fn terminate(&mut self) -> io::Result<std::process::ExitStatus> {
        use rustix::process::{Pid, Signal, kill_process};
        kill_process(Pid::from_child(&self.0), Signal::TERM)?;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Some(status) = self.0.try_wait()? {
                return Ok(status);
            }
            thread::sleep(Duration::from_millis(20));
        }
        Err(io::ErrorKind::TimedOut.into())
    }
}

impl Drop for Foreground {
    fn drop(&mut self) {
        if self.0.try_wait().is_ok_and(|s| s.is_none()) {
            #[cfg(unix)]
            if self.terminate().is_ok() {
                return;
            }
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn attached_agent(dir: &Path, args: &[&str]) -> Foreground {
    let mut agent = Foreground(cli(dir).args(args).spawn().unwrap());
    let deadline = Instant::now() + Duration::from_secs(10);
    while !dir.join("control.json").exists() {
        assert!(
            agent.0.try_wait().unwrap().is_none(),
            "foreground startup failed"
        );
        assert!(Instant::now() < deadline, "foreground startup timed out");
        thread::sleep(Duration::from_millis(20));
    }
    agent
}

#[test]
fn boot_job_stays_headless_and_accepts_cli_control_without_a_second_process() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("boot profile with spaces");
    let _cleanup = StopOnDrop(&dir);
    let args = ["--autostart", "--headless"];
    let agent = attached_agent(&dir, &args);
    let pid = u64::from(agent.0.id());
    assert_eq!(headless_pid(&run(&dir, &["status"])), pid);
    success(invoke(&dir, &args).unwrap());
    assert_eq!(headless_pid(&run(&dir, &["start"])), pid);
    assert_stopped(&run(&dir, &["stop"]));
    assert!(!dir.join("control.json").exists());
}

#[test]
fn foreground_agent_stays_attached_and_persists_changes_across_exit() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("long profile ".repeat(9) + "foreground");
    let _cleanup = StopOnDrop(&dir);
    let mut agent = attached_agent(&dir, &["--foreground"]);
    let status = run(&dir, &["status"]);
    assert_eq!(headless_pid(&status), u64::from(agent.0.id()));
    assert_eq!(status["connection"], "unpaired");
    let duplicate = invoke(&dir, &["--foreground"]).unwrap();
    assert!(!duplicate.status.success());
    assert!(!duplicate.stderr.is_empty());
    assert!(agent.0.try_wait().unwrap().is_none());

    thread::scope(|s| {
        s.spawn(|| run(&dir, &["config", "set", "--ram", "on"]));
        s.spawn(|| run(&dir, &["config", "set", "--cpu", "on", "--interval", "1"]));
    });
    let status = run(&dir, &["config"]);
    assert_eq!(status["exposure"]["cpu"], true);
    assert_eq!(status["exposure"]["memory"], true);
    assert_eq!(status["sample_interval_seconds"], 1);
    let status = run(&dir, &["config", "set", "--cpu", "off", "--memory", "off"]);
    assert_eq!(status["metrics"], json!({}));
    assert_eq!(run(&dir, &["disconnect"])["paired"], false);
    #[cfg(unix)]
    {
        let exit = agent.terminate().expect("foreground agent ignored SIGTERM");
        assert!(exit.success(), "SIGTERM did not shut down cleanly: {exit}");
        assert!(!dir.join("control.json").exists());
    }
    drop(agent);
    let stopped = run(&dir, &["status"]);
    assert_stopped(&stopped);
    assert_profile(&stopped, &status);
}

// Install this guard before starting a daemon, including when its launcher
// could fail before returning a PID. The temp directory outlives the guard.
struct StopOnDrop<'a>(&'a Path);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        if !thread::panicking() && !self.0.join("control.json").exists() {
            return;
        }
        for _ in 0..2 {
            if invoke(self.0, &["stop"]).is_ok_and(|out| out.status.success()) {
                break;
            }
        }
    }
}

#[test]
fn daemon_lifecycle_returns_ready_status_and_preserves_the_profile() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("server profile ü");
    let _cleanup = StopOnDrop(&dir);
    let initial = run(
        &dir,
        &["config", "set", "--memory", "on", "--interval", "37"],
    );
    assert_stopped(&initial);

    let first = run(&dir, &["start"]);
    let pid = headless_pid(&first);
    assert_profile(&first, &initial);
    for command in ["status", "start", "--headless"] {
        let status = run(&dir, &[command]);
        assert_eq!(headless_pid(&status), pid);
        assert_profile(&status, &initial);
    }

    let changed = run(&dir, &["config", "set", "--interval", "29"]);
    assert_eq!(changed["sample_interval_seconds"], 29);
    let restarted = run(&dir, &["restart"]);
    let replacement = headless_pid(&restarted);
    assert_ne!(replacement, pid);
    assert_profile(&restarted, &changed);
    assert_eq!(headless_pid(&run(&dir, &["status"])), replacement);

    for command in ["stop", "status", "stop"] {
        let status = run(&dir, &[command]);
        assert_stopped(&status);
        assert_profile(&status, &changed);
    }
    let resumed = run(&dir, &["restart"]);
    assert_profile(&resumed, &changed);
    assert_eq!(
        headless_pid(&resumed),
        headless_pid(&run(&dir, &["status"]))
    );
    assert_stopped(&run(&dir, &["stop"]));
}

#[test]
fn concurrent_starts_share_one_daemon_and_stopping_is_profile_scoped() {
    let temp = tempfile::tempdir().unwrap();
    let one = temp.path().join("one");
    let two = temp.path().join("two");
    let _cleanup = [StopOnDrop(&one), StopOnDrop(&two)];
    let first = run(&one, &["--headless"]);
    let first_pid = headless_pid(&first);
    assert_eq!(headless_pid(&run(&one, &["status"])), first_pid);

    let ready = Barrier::new(2);
    let (start, alias) = thread::scope(|scope| {
        let start = scope.spawn(|| {
            ready.wait();
            run(&two, &["start"])
        });
        ready.wait();
        let alias = run(&two, &["--headless"]);
        (start.join().unwrap(), alias)
    });
    let second_pid = headless_pid(&start);
    assert_eq!(headless_pid(&alias), second_pid);
    assert_profile(&alias, &start);
    assert_ne!(second_pid, first_pid);
    assert_ne!(start["device"]["id"], first["device"]["id"]);

    assert_stopped(&run(&one, &["stop"]));
    assert_eq!(headless_pid(&run(&two, &["status"])), second_pid);
    assert_stopped(&run(&two, &["stop"]));
}
