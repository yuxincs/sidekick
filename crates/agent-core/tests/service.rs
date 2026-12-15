use host_agent_core::{
    config::{Config, Exposure, SettingsPatch},
    connection::{Connector, CredentialStores, endpoint},
    credentials::{CredentialStore, FileCredentials},
    protocol::{Identity, Metrics},
    service::{Agent, AudioControl, MetricsProvider, PowerControl},
};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
struct Samples;
impl MetricsProvider for Samples {
    fn sample(&mut self, _: Exposure) -> Metrics {
        Metrics {
            cpu_percent: Some(42.0),
            memory_bytes: Some(6_100_000_123),
            cpu_temperature_c: Some(53.5),
            gpu_temperature_c: Some(64.0),
            ..Metrics::default()
        }
    }
}
struct Power(AtomicUsize);
impl PowerControl for Power {
    fn shutdown(&self) -> anyhow::Result<()> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}
fn fixture() -> (tempfile::TempDir, Arc<Agent>, Arc<Power>) {
    fixture_with(Box::new(Samples))
}
fn fixture_with(provider: Box<dyn MetricsProvider>) -> (tempfile::TempDir, Arc<Agent>, Arc<Power>) {
    let dir = tempfile::tempdir().unwrap();
    let power = Arc::new(Power(AtomicUsize::new(0)));
    let agent = Agent::new(
        Config::default(),
        dir.path().join("config.json"),
        Identity {
            id: String::new(),
            name: "Test".into(),
            os: "test".into(),
            version: "0.2.0".into(),
        },
        provider,
        power.clone(),
        Arc::new(AudioStub::default()),
    );
    (dir, agent, power)
}
#[test]
fn disabled_metrics_are_filtered_even_for_a_misbehaving_provider() {
    let (_dir, agent, _) = fixture();
    agent.refresh();
    assert!(agent.subscribe().borrow().metrics.cpu_percent.is_none());
    agent
        .set_exposure(Exposure {
            cpu: true,
            ..Exposure::default()
        })
        .unwrap();
    agent.refresh();
    assert_eq!(agent.subscribe().borrow().metrics.cpu_percent, Some(42.0));
    agent.set_exposure(Exposure::default()).unwrap();
    assert!(agent.subscribe().borrow().metrics.cpu_percent.is_none());
}
#[test]
fn ram_is_an_exact_byte_count_only_while_shared() {
    let (_dir, agent, _) = fixture();
    let metrics = || serde_json::to_value(&agent.subscribe().borrow().metrics).unwrap();
    agent.refresh();
    assert_eq!(metrics(), serde_json::json!({}));
    agent
        .set_exposure(Exposure {
            memory: true,
            ..Exposure::default()
        })
        .unwrap();
    agent.refresh();
    assert_eq!(
        metrics(),
        serde_json::json!({"memory_bytes": 6_100_000_123_u64})
    );
    agent.set_exposure(Exposure::default()).unwrap();
    assert_eq!(metrics(), serde_json::json!({}));
}
#[test]
fn temperatures_are_private_independent_and_cleared_on_revocation() {
    let (dir, agent, _) = fixture();
    let metrics = || serde_json::to_value(&agent.subscribe().borrow().metrics).unwrap();
    agent.refresh();
    assert_eq!(metrics(), serde_json::json!({}));
    let both = Exposure {
        cpu_temperature: true,
        gpu_temperature: true,
        ..Exposure::default()
    };
    agent.set_exposure(both).unwrap();
    agent.refresh();
    assert_eq!(
        metrics(),
        serde_json::json!({"cpu_temperature_c": 53.5, "gpu_temperature_c": 64.0})
    );
    let gpu = Exposure {
        cpu_temperature: false,
        ..both
    };
    agent.set_exposure(gpu).unwrap();
    assert_eq!(metrics(), serde_json::json!({"gpu_temperature_c": 64.0}));
    assert_eq!(
        Config::load_or_create(&dir.path().join("config.json"))
            .unwrap()
            .exposure,
        gpu
    );
    agent.refresh();
    agent.set_exposure(both).unwrap();
    assert_eq!(metrics(), serde_json::json!({"gpu_temperature_c": 64.0}));
    agent.set_exposure(Exposure::default()).unwrap();
    assert_eq!(metrics(), serde_json::json!({}));
}

#[test]
fn late_readings_cannot_restore_a_revoked_temperature() {
    use std::sync::mpsc;
    use std::time::Duration;
    struct SlowProvider(mpsc::Sender<()>, mpsc::Receiver<()>);
    impl MetricsProvider for SlowProvider {
        fn sample(&mut self, _: Exposure) -> Metrics {
            self.0.send(()).unwrap();
            self.1.recv_timeout(Duration::from_secs(5)).unwrap();
            Metrics {
                cpu_temperature_c: Some(55.0),
                ..Metrics::default()
            }
        }
    }
    let (start, started) = mpsc::channel();
    let (resume, wait) = mpsc::channel();
    let (_dir, agent, _) = fixture_with(Box::new(SlowProvider(start, wait)));
    let enabled = Exposure {
        cpu_temperature: true,
        ..Exposure::default()
    };
    agent.set_exposure(enabled).unwrap();
    let worker = agent.clone();
    let read = std::thread::spawn(move || worker.refresh());
    started.recv_timeout(Duration::from_secs(5)).unwrap();
    agent.set_exposure(Exposure::default()).unwrap();
    agent.set_exposure(enabled).unwrap();
    resume.send(()).unwrap();
    read.join().unwrap();
    assert!(
        agent
            .subscribe()
            .borrow()
            .metrics
            .cpu_temperature_c
            .is_none()
    );
}

#[tokio::test]
async fn changing_the_interval_reschedules_the_running_sampler() {
    use std::time::Duration;
    let (_dir, agent, _) = fixture();
    let mut snapshots = agent.subscribe();
    let worker = tokio::spawn(agent.clone().watch_metrics());
    tokio::time::timeout(Duration::from_secs(4), async {
        snapshots.changed().await.unwrap();
        agent
            .configure(SettingsPatch {
                sample_interval_seconds: Some(1),
                ..SettingsPatch::default()
            })
            .unwrap();
        // One immediate sample, then a periodic one before the original five-second tick.
        snapshots.changed().await.unwrap();
        snapshots.changed().await.unwrap();
    })
    .await
    .expect("the sampler should use the new interval without a restart");
    worker.abort();
}

#[tokio::test]
async fn enabling_a_sensor_requests_a_sample_before_the_next_tick() {
    use std::time::Duration;
    let (_dir, agent, _) = fixture();
    let mut snapshots = agent.subscribe();
    let worker = tokio::spawn(agent.clone().watch_metrics());
    tokio::time::timeout(Duration::from_secs(2), async {
        snapshots.changed().await.unwrap();
        agent
            .set_exposure(Exposure {
                cpu_temperature: true,
                ..Exposure::default()
            })
            .unwrap();
        snapshots
            .wait_for(|s| s.metrics.cpu_temperature_c == Some(53.5))
            .await
            .unwrap();
        agent
            .set_exposure(Exposure {
                gpu_temperature: true,
                ..Exposure::default()
            })
            .unwrap();
        snapshots
            .wait_for(|s| {
                s.metrics.gpu_temperature_c == Some(64.0) && s.metrics.cpu_temperature_c.is_none()
            })
            .await
            .unwrap();
    })
    .await
    .expect("temperature samples should not wait for the five-second interval");
    worker.abort();
}

#[test]
fn local_permission_checks_and_duplicate_ids_are_authoritative() {
    let (_dir, agent, power) = fixture();
    assert!(agent.execute("a", "shutdown", deadline()).is_err());
    agent
        .set_exposure(Exposure {
            shutdown: true,
            ..Exposure::default()
        })
        .unwrap();
    agent.execute("b", "shutdown", deadline()).unwrap();
    assert!(agent.execute("b", "shutdown", deadline()).is_err());
    assert!(agent.execute("c", "unknown", deadline()).is_err());
    agent.set_exposure(Exposure::default()).unwrap();
    assert!(agent.execute("d", "shutdown", deadline()).is_err());
    assert_eq!(power.0.load(Ordering::SeqCst), 1);
}

#[test]
fn concurrent_partial_edits_merge_and_persist() {
    let (dir, agent, _) = fixture();
    let previous = agent.exposure();
    let ui = SettingsPatch::between(
        previous,
        Exposure {
            memory: true,
            ..previous
        },
    );
    let cli = SettingsPatch {
        cpu: Some(true),
        cpu_temperature: Some(true),
        sample_interval_seconds: Some(3600),
        ..SettingsPatch::default()
    };
    let start = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            start.wait();
            agent.configure(ui).unwrap();
        });
        start.wait();
        agent.configure(cli).unwrap();
    });
    let saved = Config::load_or_create(&dir.path().join("config.json")).unwrap();
    assert_eq!(
        saved.exposure,
        Exposure {
            cpu: true,
            memory: true,
            cpu_temperature: true,
            ..Exposure::default()
        }
    );
    assert_eq!(agent.exposure(), saved.exposure);
    assert_eq!(agent.sample_interval_seconds(), 3600);
    assert_eq!(saved.sample_interval_seconds, 3600);
}

#[test]
fn patch_revocation_clears_readings_and_denies_actions_immediately() {
    let (_dir, agent, power) = fixture();
    let previous = Exposure {
        cpu: true,
        gpu_temperature: true,
        shutdown: true,
        audio: true,
        ..Exposure::default()
    };
    agent
        .configure(SettingsPatch::between(Exposure::default(), previous))
        .unwrap();
    agent.refresh();
    agent.execute("mute", "mute", deadline()).unwrap();
    assert_eq!(agent.subscribe().borrow().metrics.audio_muted, Some(true));
    assert_eq!(agent.subscribe().borrow().metrics.cpu_percent, Some(42.0));

    let next = Exposure {
        gpu_temperature: true,
        ..Exposure::default()
    };
    agent
        .configure(SettingsPatch::between(previous, next))
        .unwrap();
    let snapshots = agent.subscribe();
    assert_eq!(snapshots.borrow().exposure, next);
    assert_eq!(
        serde_json::to_value(&snapshots.borrow().metrics).unwrap(),
        serde_json::json!({"gpu_temperature_c": 64.0})
    );
    assert!(agent.execute("unmute", "unmute", deadline()).is_err());
    assert!(agent.execute("shutdown", "shutdown", deadline()).is_err());
    assert_eq!(power.0.load(Ordering::SeqCst), 0);
}

#[test]
fn invalid_settings_cannot_apply_part_of_a_patch() {
    let (dir, agent, _) = fixture();
    assert!(serde_json::from_str::<SettingsPatch>(r#"{"cpu":true,"device_id":"other"}"#).is_err());
    agent
        .configure(SettingsPatch {
            cpu: Some(true),
            ..SettingsPatch::default()
        })
        .unwrap();
    let path = dir.path().join("config.json");
    let original = std::fs::read(&path).unwrap();
    let snapshots = agent.subscribe();
    for seconds in [0, 3601] {
        assert!(
            agent
                .configure(SettingsPatch {
                    cpu: Some(false),
                    shutdown: Some(true),
                    sample_interval_seconds: Some(seconds),
                    ..SettingsPatch::default()
                })
                .is_err()
        );
        assert!(agent.exposure().cpu);
        assert!(!agent.exposure().shutdown);
        assert_eq!(agent.sample_interval_seconds(), 5);
        assert!(!snapshots.has_changed().unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), original);
    }
}

#[test]
fn failed_settings_write_preserves_policy() {
    let (dir, agent, _) = fixture();
    std::fs::create_dir(dir.path().join("config.json")).unwrap();
    let snapshots = agent.subscribe();
    assert!(
        agent
            .configure(SettingsPatch {
                shutdown: Some(true),
                audio: Some(true),
                sample_interval_seconds: Some(10),
                ..SettingsPatch::default()
            })
            .is_err()
    );
    assert_eq!(agent.exposure(), Exposure::default());
    assert_eq!(agent.sample_interval_seconds(), 5);
    assert!(!snapshots.has_changed().unwrap());
}
mod credential_fallback {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use host_agent_core::{
        config::CredentialStorage::{File, Platform},
        connection::PairingEvent,
    };
    use serde_json::{Value, json};
    use std::{collections::HashMap, sync::Mutex, time::Duration};
    use tokio::net::TcpListener;
    use tokio_tungstenite::{accept_async, tungstenite::Message};

    const CODE: &str = "ABCD-EFGH-JKMN-PQRS";
    const SECRET: &str = "test-credential-that-must-never-appear-in-config";

    #[derive(Default)]
    struct Store {
        locked: bool,
        read_only: bool,
        values: Mutex<HashMap<String, String>>,
    }

    impl CredentialStore for Store {
        fn prepare(&self) -> anyhow::Result<()> {
            anyhow::ensure!(!self.locked, "Keychain locked");
            Ok(())
        }
        fn get(&self, id: &str) -> anyhow::Result<String> {
            Ok(self.values.lock().unwrap()[id].clone())
        }
        fn set(&self, id: &str, secret: &str) -> anyhow::Result<()> {
            assert!(!self.locked);
            anyhow::ensure!(!self.read_only, "Write refused");
            self.values.lock().unwrap().insert(id.into(), secret.into());
            Ok(())
        }
        fn delete(&self, id: &str) -> anyhow::Result<()> {
            self.values.lock().unwrap().remove(id);
            Ok(())
        }
    }

    #[tokio::test]
    async fn declining_or_lacking_a_distinct_fallback_never_claims_a_code() {
        let (_dir, agent, _) = fixture();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let locked = Arc::new(Store {
            locked: true,
            ..Store::default()
        });
        let files = Arc::new(Store::default());
        let connector = |platform, file| {
            Connector::new(agent.clone(), CredentialStores { platform, file }, true)
        };
        let client = connector(locked.clone(), Some(files.clone()));
        let error = client.pair(base.clone(), CODE.into()).await.unwrap_err();
        assert_eq!(error.to_string(), "Keychain locked");
        let mut prompted = false;
        let error = client
            .pair_interactive(base.clone(), CODE.into(), Platform, |event| {
                assert!(matches!(
                    event,
                    PairingEvent::FileFallback {
                        timeout_seconds: 120,
                        ..
                    }
                ));
                prompted = true;
                std::future::ready(false)
            })
            .await
            .unwrap_err();
        assert!(prompted && !client.is_pairing());
        assert_eq!(error.to_string(), "Keychain locked");
        for (client, storage) in [
            (connector(locked.clone(), None), Platform),
            (connector(locked.clone(), Some(locked.clone())), Platform),
            (connector(files.clone(), Some(locked)), File),
        ] {
            let error = client
                .pair_interactive(base.clone(), CODE.into(), storage, async |_| {
                    panic!("No fallback should be offered")
                })
                .await
                .unwrap_err();
            assert_eq!(error.to_string(), "Keychain locked");
        }
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert!(files.values.lock().unwrap().is_empty());
        assert!(agent.enrollment().is_none());
    }

    async fn approve(listener: TcpListener, expect_ack: bool) {
        let mut ws = accept_async(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        let claim = ws.next().await.unwrap().unwrap();
        let claim: Value = serde_json::from_slice(&claim.into_data()).unwrap();
        let instance = uuid::Uuid::new_v4();
        for message in [
            json!({"type":"pending","comparison":"012345"}),
            json!({"type":"credential","device_id":claim["device"]["id"],"instance_id":instance,"token":SECRET}),
        ] {
            ws.send(Message::text(message.to_string())).await.unwrap();
        }
        let ack = ws.next().await;
        if expect_ack {
            let ack: Value = serde_json::from_slice(&ack.unwrap().unwrap().into_data()).unwrap();
            assert_eq!(ack, json!({"type":"credential_saved"}));
            ws.send(Message::text(
                json!({"type":"paired","instance_id":instance}).to_string(),
            ))
            .await
            .unwrap();
        } else {
            assert!(!matches!(ack, Some(Ok(Message::Text(_)))));
        }
    }

    #[tokio::test]
    async fn fallback_requires_consent_before_pairing_and_after_a_late_write_failure() {
        for (locked, accept) in [(true, true), (false, true), (false, false)] {
            let (dir, agent, _) = fixture();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let files = Arc::new(Store::default());
            let stores = CredentialStores {
                platform: Arc::new(Store {
                    locked,
                    read_only: !locked,
                    ..Store::default()
                }),
                file: Some(files.clone()),
            };
            let client = Connector::new(agent.clone(), stores, true);
            let mut events = Vec::new();
            let pair = client.pair_interactive(base, CODE.into(), Platform, |event| match event {
                PairingEvent::Approval(number) => {
                    assert_eq!(number, "012345");
                    events.push("approval");
                    futures_util::future::Either::Left(std::future::pending())
                }
                PairingEvent::FileFallback {
                    reason,
                    timeout_seconds,
                } => {
                    assert_eq!(
                        reason,
                        if locked {
                            "Keychain locked"
                        } else {
                            "Write refused"
                        }
                    );
                    assert_eq!(timeout_seconds, if locked { 120 } else { 12 });
                    events.push("fallback");
                    futures_util::future::Either::Right(std::future::ready(accept))
                }
            });
            let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(pair, approve(listener, accept))
            })
            .await
            .unwrap();
            assert_eq!(
                events,
                if locked {
                    ["fallback", "approval"]
                } else {
                    ["approval", "fallback"]
                }
            );
            if accept {
                result.unwrap();
                let path = dir.path().join("config.json");
                let saved = Config::load_or_create(&path).unwrap().enrollment.unwrap();
                assert_eq!(saved.credential_store, File);
                assert_eq!(files.get(&saved.credential_id).unwrap(), SECRET);
                assert!(!std::fs::read_to_string(path).unwrap().contains(SECRET));
            } else {
                assert_eq!(result.unwrap_err().to_string(), "Write refused");
                assert!(agent.enrollment().is_none());
                assert!(files.values.lock().unwrap().is_empty());
            }
        }
    }
}

#[test]
fn credentials_are_separate_private_files_and_reject_traversal() {
    let directory = tempfile::tempdir().unwrap();
    let store = FileCredentials(directory.path().join("credentials"));
    let key = uuid::Uuid::new_v4().to_string();
    store.set(&key, "secret").unwrap();
    assert_eq!(store.get(&key).unwrap(), "secret");
    assert!(store.set("../escape", "bad").is_err());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(directory.path().join("credentials").join(&key))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    store.delete(&key).unwrap();
    assert!(store.get(&key).is_err());
}
#[test]
fn production_connections_require_https_and_clean_addresses() {
    for url in [
        "http://ha.local:8123",
        "http://127.0.0.1:8123",
        "https://user:pass@ha.local",
        "https://ha.local/?token=secret",
        "https://ha.local/#secret",
    ] {
        assert!(endpoint(url, "/api/sidekick/ws", false).is_err(), "{url}");
    }
    assert_eq!(
        endpoint("https://ha.local:8123/", "/api/sidekick/ws", false).unwrap(),
        "wss://ha.local:8123/api/sidekick/ws"
    );
    assert!(endpoint("http://127.0.0.1:8123", "/api/sidekick/ws", true).is_ok());
    assert!(endpoint("http://192.168.1.2:8123", "/api/sidekick/ws", true).is_err());
}
#[test]
fn old_config_migrates_without_losing_device_or_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let id = uuid::Uuid::new_v4();
    std::fs::write(&path,format!(r#"{{"device_id":"{id}","token":"old-key","port":9176,"exposure":{{"cpu":true,"memory":false,"shutdown":false}},"sample_interval_seconds":5}}"#)).unwrap();
    let config = Config::load_or_create(&path).unwrap();
    assert_eq!(config.device_id, id);
    assert!(config.exposure.cpu);
    assert!(!config.exposure.cpu_temperature && !config.exposure.gpu_temperature);
    assert!(config.enrollment.is_none());
    config.save(&path).unwrap();
    assert!(!std::fs::read_to_string(path).unwrap().contains("old-key"));
}

#[derive(Default)]
struct AudioStub(std::sync::atomic::AtomicBool);
impl AudioControl for AudioStub {
    fn subscribe(&self) -> anyhow::Result<host_agent_core::audio::AudioSubscription> {
        anyhow::bail!("Action-only test")
    }
    fn muted(&self) -> anyhow::Result<bool> {
        Ok(self.0.load(std::sync::atomic::Ordering::SeqCst))
    }
    fn set_muted(&self, muted: bool) -> anyhow::Result<()> {
        self.0.store(muted, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}

#[test]
fn audio_is_opt_in_reports_real_state_and_never_changes_volume() {
    let (_dir, agent, _) = fixture();
    assert!(agent.execute("disabled", "mute", deadline()).is_err());
    agent.refresh();
    assert!(agent.subscribe().borrow().metrics.audio_muted.is_none());
    agent
        .set_exposure(Exposure {
            audio: true,
            ..Exposure::default()
        })
        .unwrap();
    agent.refresh();
    assert!(agent.subscribe().borrow().metrics.audio_muted.is_none());
    agent.execute("mute", "mute", deadline()).unwrap();
    assert_eq!(agent.subscribe().borrow().metrics.audio_muted, Some(true));
    assert!(agent.execute("mute", "unmute", deadline()).is_err());
    assert_eq!(agent.subscribe().borrow().metrics.audio_muted, Some(true));
    agent.execute("unmute", "unmute", deadline()).unwrap();
    assert_eq!(agent.subscribe().borrow().metrics.audio_muted, Some(false));
    agent.set_exposure(Exposure::default()).unwrap();
    assert!(agent.subscribe().borrow().metrics.audio_muted.is_none());
    assert!(agent.execute("revoked", "unmute", deadline()).is_err());
}

#[test]
fn audio_errors_remain_unknown_and_disabled_audio_is_never_queried() {
    struct Unavailable(AtomicUsize);
    impl AudioControl for Unavailable {
        fn subscribe(&self) -> anyhow::Result<host_agent_core::audio::AudioSubscription> {
            anyhow::bail!("No output")
        }
        fn muted(&self) -> anyhow::Result<bool> {
            self.0.fetch_add(1, Ordering::SeqCst);
            anyhow::bail!("No output")
        }
        fn set_muted(&self, _: bool) -> anyhow::Result<()> {
            anyhow::bail!("No output")
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let audio = Arc::new(Unavailable(AtomicUsize::new(0)));
    let agent = Agent::new(
        Config::default(),
        dir.path().join("config.json"),
        Identity {
            id: String::new(),
            name: "Test".into(),
            os: "test".into(),
            version: "test".into(),
        },
        Box::new(Samples),
        Arc::new(Power(AtomicUsize::new(0))),
        audio.clone(),
    );
    agent.refresh();
    assert_eq!(audio.0.load(Ordering::SeqCst), 0);
    agent
        .set_exposure(Exposure {
            audio: true,
            ..Exposure::default()
        })
        .unwrap();
    agent.refresh();
    assert_eq!(audio.0.load(Ordering::SeqCst), 0);
    assert!(agent.execute("failed", "mute", deadline()).is_err());
    assert!(agent.subscribe().borrow().metrics.audio_muted.is_none());
}

fn deadline() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
        + 10_000
}

#[test]
fn expired_audio_actions_never_reach_the_os() {
    let (_dir, agent, _) = fixture();
    agent
        .set_exposure(Exposure {
            audio: true,
            ..Exposure::default()
        })
        .unwrap();
    assert!(
        agent
            .execute("expired", "mute", 1)
            .unwrap_err()
            .to_string()
            .contains("expired")
    );
    agent.refresh();
    assert!(agent.subscribe().borrow().metrics.audio_muted.is_none());
}
