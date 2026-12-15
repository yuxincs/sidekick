use crate::{
    audio::AudioSubscription,
    config::{Config, Enrollment, Exposure, SettingsPatch},
    protocol::{Identity, Metrics, PROTOCOL_VERSION, Snapshot},
};
use anyhow::{Result, bail};
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tokio::sync::{Notify, watch};

pub trait MetricsProvider: Send {
    fn sample(&mut self, exposure: Exposure) -> Metrics;
}

pub trait PowerControl: Send + Sync {
    /// Return only after the OS accepts the request, or return an error.
    fn shutdown(&self) -> Result<()>;
}

pub trait AudioControl: Send + Sync {
    fn muted(&self) -> Result<bool>;
    fn set_muted(&self, muted: bool) -> Result<()>;
    fn subscribe(&self) -> Result<AudioSubscription>;
}

struct Inner {
    config: Config,
    metrics: Metrics,
    exposure_generation: u64,
    recent_actions: VecDeque<String>,
    audio_generation: u64,
}

pub struct Agent {
    inner: Mutex<Inner>,
    provider: Mutex<Box<dyn MetricsProvider>>,
    identity: Identity,
    config_path: PathBuf,
    power: Arc<dyn PowerControl>,
    audio: Arc<dyn AudioControl>,
    updates: watch::Sender<Snapshot>,
    sample_requested: Notify,
    audio_policy: watch::Sender<u64>,
}

impl Agent {
    pub fn new(
        config: Config,
        config_path: PathBuf,
        mut identity: Identity,
        provider: Box<dyn MetricsProvider>,
        power: Arc<dyn PowerControl>,
        audio: Arc<dyn AudioControl>,
    ) -> Arc<Self> {
        identity.id = config.device_id.to_string();
        let snapshot = Snapshot {
            protocol: PROTOCOL_VERSION,
            device: identity.clone(),
            exposure: config.exposure,
            metrics: Metrics::default(),
        };
        let (updates, _) = watch::channel(snapshot);
        let (audio_policy, _) = watch::channel(0);
        Arc::new(Self {
            inner: Mutex::new(Inner {
                config,
                metrics: Metrics::default(),
                exposure_generation: 0,
                recent_actions: VecDeque::new(),
                audio_generation: 0,
            }),
            provider: Mutex::new(provider),
            identity,
            config_path,
            power,
            audio,
            updates,
            sample_requested: Notify::new(),
            audio_policy,
        })
    }

    fn publish(&self, inner: &Inner) {
        self.updates.send_replace(Snapshot {
            protocol: PROTOCOL_VERSION,
            device: self.identity.clone(),
            exposure: inner.config.exposure,
            metrics: inner.metrics.clone(),
        });
    }

    pub fn subscribe(&self) -> watch::Receiver<Snapshot> {
        self.updates.subscribe()
    }

    pub fn enrollment(&self) -> Option<Enrollment> {
        self.inner.lock().unwrap().config.enrollment.clone()
    }

    pub fn set_enrollment(&self, enrollment: Option<Enrollment>) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        let mut next = inner.config.clone();
        next.enrollment = enrollment;
        next.save(&self.config_path)?;
        inner.config = next;
        Ok(())
    }

    pub fn exposure(&self) -> Exposure {
        self.inner.lock().unwrap().config.exposure
    }

    pub fn sample_interval_seconds(&self) -> u64 {
        self.inner.lock().unwrap().config.sample_interval_seconds
    }

    pub fn set_exposure(&self, exposure: Exposure) -> Result<()> {
        self.update_settings(|config| config.exposure = exposure)
    }

    pub fn configure(&self, patch: SettingsPatch) -> Result<()> {
        self.update_settings(|config| patch.apply_to(config))
    }

    fn update_settings(&self, update: impl FnOnce(&mut Config)) -> Result<()> {
        // Merge under the same lock as persistence so unrelated edits cannot race.
        let mut inner = self.inner.lock().unwrap();
        let mut next = inner.config.clone();
        update(&mut next);
        let previous = inner.config.exposure;
        let exposure = next.exposure;
        let interval_changed = inner.config.sample_interval_seconds != next.sample_interval_seconds;
        if previous == exposure && !interval_changed {
            return Ok(());
        }
        next.save(&self.config_path)?;
        inner.config = next;
        if previous != exposure {
            inner.exposure_generation = inner.exposure_generation.wrapping_add(1);
            // Remove revoked values from the cache without interrupting unrelated sensors.
            inner.metrics.apply_exposure(exposure);
            if previous.audio != exposure.audio {
                inner.audio_generation = inner.audio_generation.wrapping_add(1);
                self.audio_policy.send_replace(inner.audio_generation);
            }
            self.publish(&inner);
        }
        if interval_changed
            || (exposure.cpu && !previous.cpu)
            || (exposure.memory && !previous.memory)
            || (exposure.cpu_temperature && !previous.cpu_temperature)
            || (exposure.gpu_temperature && !previous.gpu_temperature)
        {
            self.sample_requested.notify_one();
        }
        Ok(())
    }

    /// Sample immediately on startup, sensor enablement, or an interval change.
    /// Avoid replaying missed intervals after a system sleep or slow driver call.
    pub async fn watch_metrics(self: Arc<Self>) {
        use tokio::time::{Duration, MissedTickBehavior, interval};
        let new_timer = || {
            let mut timer = interval(Duration::from_secs(self.sample_interval_seconds()));
            timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
            timer
        };
        let mut timer = new_timer();
        loop {
            tokio::select! {
                _ = timer.tick() => {}
                _ = self.sample_requested.notified() => {
                    timer = new_timer();
                    continue;
                }
            }
            let worker = self.clone();
            if tokio::task::spawn_blocking(move || worker.refresh())
                .await
                .is_err()
            {
                break;
            }
        }
    }

    pub fn refresh(&self) {
        // Drivers may block. Serialize samples without holding up settings or audio.
        let mut provider = self.provider.lock().unwrap();
        let (exposure, generation) = {
            let inner = self.inner.lock().unwrap();
            (inner.config.exposure, inner.exposure_generation)
        };
        let mut metrics = provider.sample(exposure);
        let mut inner = self.inner.lock().unwrap();
        // Discard in-flight readings even if a permission was revoked and re-enabled.
        if inner.exposure_generation != generation {
            return;
        }
        metrics.audio_muted = inner.metrics.audio_muted;
        metrics.apply_exposure(exposure);
        inner.metrics = metrics;
        self.publish(&inner);
    }

    fn audio_state(&self) -> (bool, u64) {
        let inner = self.inner.lock().unwrap();
        (inner.config.exposure.audio, inner.audio_generation)
    }

    fn publish_audio(&self, generation: u64, value: Option<bool>) {
        let mut inner = self.inner.lock().unwrap();
        if inner.config.exposure.audio
            && inner.audio_generation == generation
            && inner.metrics.audio_muted != value
        {
            inner.metrics.audio_muted = value;
            self.publish(&inner);
        }
    }

    async fn read_audio(self: &Arc<Self>, generation: u64) -> bool {
        let audio = self.audio.clone();
        let value = tokio::task::spawn_blocking(move || audio.muted().ok())
            .await
            .unwrap_or(None);
        self.publish_audio(generation, value);
        value.is_some()
    }

    /// Register first, read current state, then wait for notifications. Retries only
    /// re-establish failed subscriptions; a healthy backend is never polled.
    pub async fn watch_audio(self: Arc<Self>) {
        use std::time::Duration;
        let mut policy = self.audio_policy.subscribe();
        let mut retry = Duration::from_secs(1);
        loop {
            policy.borrow_and_update();
            let (enabled, generation) = self.audio_state();
            if !enabled {
                if policy.changed().await.is_err() {
                    return;
                }
                continue;
            }
            let audio = self.audio.clone();
            let subscription = tokio::select! {
                _ = policy.changed() => continue,
                result = tokio::task::spawn_blocking(move || audio.subscribe()) => result,
            };
            let mut reconnect_immediately = false;
            if let Ok(Ok(mut subscription)) = subscription {
                let mut initial = true;
                let mut available = true;
                loop {
                    if initial {
                        initial = false;
                    } else {
                        match tokio::select! {
                            _ = policy.changed() => { reconnect_immediately = true; break; },
                            event = subscription.events.next() => event,
                            _ = tokio::time::sleep(retry), if !available => {
                                retry = (retry * 2).min(Duration::from_secs(30));
                                reconnect_immediately = true;
                                break;
                            },
                        } {
                            Some(true) => {
                                reconnect_immediately = true;
                                break;
                            }
                            Some(false) => {}
                            None => break,
                        }
                    }
                    available = tokio::select! {
                        _ = policy.changed() => { reconnect_immediately = true; break; },
                        healthy = self.read_audio(generation) => healthy,
                    };
                    if available {
                        retry = Duration::from_secs(1);
                    }
                }
            }
            if reconnect_immediately {
                // A routine device refresh is not a failed state read. Keep the
                // last value until the new subscription supplies a value/error.
                continue;
            }
            self.publish_audio(generation, None);
            tokio::select! {
                _ = policy.changed() => {},
                _ = tokio::time::sleep(retry) => { retry = (retry * 2).min(Duration::from_secs(30)); },
            }
        }
    }

    pub fn execute(&self, id: &str, action: &str, expires_at: u64) -> Result<()> {
        if id.is_empty() || id.len() > 128 {
            bail!("Invalid action ID");
        }
        {
            let mut inner = self.inner.lock().unwrap();
            // Re-check after acquiring the host-operation lock: a queued worker may have expired.
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_millis() as u64;
            if expires_at <= now || expires_at > now.saturating_add(30_000) {
                bail!("Action expired or clocks are out of sync");
            }
            match action {
                "shutdown" if !inner.config.exposure.shutdown => {
                    bail!("Shutdown is disabled locally")
                }
                "mute" | "unmute" if !inner.config.exposure.audio => {
                    bail!("Audio control is disabled locally")
                }
                "shutdown" | "mute" | "unmute" => {}
                _ => bail!("Unknown action"),
            }
            if inner.recent_actions.iter().any(|seen| seen == id) {
                bail!("Duplicate action ID");
            }
            inner.recent_actions.push_back(id.to_owned());
            if inner.recent_actions.len() > 256 {
                inner.recent_actions.pop_front();
            }
            if action == "mute" || action == "unmute" {
                let result = self.audio.set_muted(action == "mute");
                // Never optimistically report the requested state as the OS state.
                inner.metrics.audio_muted = self.audio.muted().ok();
                self.publish(&inner);
                return result;
            }
        }
        self.power.shutdown()
    }
}
