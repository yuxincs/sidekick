//! Exercise the packaged entry point. Every command uses a disposable profile.
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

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

fn run(dir: &Path, args: &[&str]) -> Value {
    let output = cli(dir).args(args).arg("--json").output().unwrap();
    serde_json::from_str(&success(output)).unwrap()
}

#[test]
fn help_errors_and_invalid_inputs_leave_the_profile_untouched() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("new profile");
    for args in [
        &["--help"][..],
        &["--version"],
        &["config", "set", "--help"],
        &["pair", "--help"],
    ] {
        assert!(!success(cli(&dir).args(args).output().unwrap()).is_empty());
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
        &["startup", "boot"],
        &["--headless", "status"],
        &["--json"],
    ] {
        let output = cli(&dir).args(args).output().unwrap();
        assert!(!output.status.success(), "{args:?}");
        assert!(!output.stderr.is_empty());
        assert!(!String::from_utf8_lossy(&output.stderr).contains("sensitive"));
    }
    let mut child = cli(&dir)
        .args(["pair", "https://ha.local", "--code-stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"my-secret-input\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(!output.status.success());
    assert!(!format!("{output:?}").contains("my-secret-input"));
    assert!(!dir.exists());
}

#[test]
fn offline_updates_preserve_identity_and_do_not_disclose_enrollment() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let initial = run(dir, &["config", "show"]);
    assert_eq!(initial["running"], false);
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
    let text = success(cli(dir).arg("status").output().unwrap());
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
    let output = cli(dir)
        .args(["config", "set", "--shutdown", "on"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("restart"));
    drop(lock);
    assert_eq!(run(dir, &["status"]), original);
}

struct Running(Child);
impl Drop for Running {
    fn drop(&mut self) {
        if self.0.try_wait().is_ok_and(|s| s.is_none()) {
            #[cfg(unix)]
            {
                use rustix::process::{Pid, Signal, kill_process};
                let _ = kill_process(Pid::from_child(&self.0), Signal::TERM);
                for _ in 0..100 {
                    if self.0.try_wait().is_ok_and(|s| s.is_some()) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
            }
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[test]
fn commands_reach_the_running_headless_agent_and_persist_across_exit() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("long profile ".repeat(9));
    let mut agent = Running(cli(&dir).arg("--headless").spawn().unwrap());
    let deadline = Instant::now() + Duration::from_secs(10);
    while !dir.join("control.json").exists() {
        assert!(
            agent.0.try_wait().unwrap().is_none(),
            "headless startup failed"
        );
        assert!(Instant::now() < deadline, "headless startup timed out");
        thread::sleep(Duration::from_millis(20));
    }
    let status = run(&dir, &["status"]);
    assert_eq!(status["running"], true);
    assert_eq!(status["headless"], true);
    assert_eq!(status["connection"], "unpaired");
    assert!(
        !cli(&dir)
            .arg("--headless")
            .output()
            .unwrap()
            .status
            .success()
    );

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
    drop(agent);
    #[cfg(unix)]
    assert!(!dir.join("control.json").exists());
    let stopped = run(&dir, &["status"]);
    assert_eq!(stopped["running"], false);
    assert_eq!(stopped["device"], status["device"]);
    assert_eq!(stopped["exposure"], status["exposure"]);
    assert_eq!(stopped["sample_interval_seconds"], 1);
}
